use egui::{
    pos2, vec2, Align, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily,
    FontId, Frame, Layout, Margin, Rect, Response, RichText, Sense, Shape, Stroke, StrokeKind,
    Style, TextStyle, Ui, Visuals,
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
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("ds_has_segoe_bold"), true));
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

fn bold_font(ui: &Ui, size: f32) -> FontId {
    let has_bold = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(egui::Id::new("ds_has_segoe_bold")).unwrap_or(false));
    if has_bold {
        FontId::new(size, FontFamily::Name("SegoeBold".into()))
    } else {
        FontId::proportional(size)
    }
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
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.2, Color32::from_rgb(104, 92, 132));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.3, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    visuals.widgets.inactive.expansion = 0.0;

    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.2, ACCENT_WINE_BRIGHT);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.3, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = ACCENT_WINE;
    visuals.widgets.active.weak_bg_fill = ACCENT_WINE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.2, ACCENT_WINE_BRIGHT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.3, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = BG_SELECTED;
    visuals.widgets.open.weak_bg_fill = BG_SELECTED;
    visuals.widgets.open.bg_stroke = Stroke::new(1.2, ACCENT_WINE_BRIGHT);
    visuals.widgets.open.fg_stroke = Stroke::new(1.3, Color32::WHITE);
    visuals.widgets.open.corner_radius = CornerRadius::same(8);
    visuals.widgets.open.expansion = 0.0;

    visuals.striped = true;
    visuals.hyperlink_color = ACCENT_WINE_SOFT;

    let mut style = Style {
        visuals,
        ..Default::default()
    };
    style.spacing.item_spacing = vec2(8.0, 8.0);
    style.spacing.button_padding = vec2(12.0, 6.0);
    style.spacing.interact_size = vec2(40.0, CONTROL_HEIGHT);
    style.spacing.combo_height = 240.0;
    style.spacing.scroll.bar_width = 7.0;
    style.spacing.scroll.floating = true;

    style.text_styles.insert(TextStyle::Heading, FontId::proportional(20.0));
    style.text_styles.insert(TextStyle::Body, FontId::proportional(13.0));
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
        .inner_margin(Margin::same(16))
}

/// Highlighted hero card with subtle wine-red glow border.
pub fn hero_card_frame() -> Frame {
    Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_WINE_GLOW))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(16))
}

/// Compact toolbar surface.
pub fn toolbar_frame() -> Frame {
    Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 8))
}

/// Wraps a `Frame` so every card always stretches across 100% of its available container width.
pub fn full_width_card(ui: &mut Ui, frame: Frame, add_contents: impl FnOnce(&mut Ui)) {
    frame.show(ui, |ui| {
        let w = ui.available_width().max(0.0);
        ui.set_min_width(w);
        add_contents(ui);
    });
}

/// Renders a responsive aligned path-picker row (`label` + full-width `TextEdit` + secondary button).
/// Returns `true` when the browse button is clicked.
pub fn path_picker_row(
    ui: &mut Ui,
    label: &str,
    label_w: f32,
    value: &mut String,
    btn_label: &str,
) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        let avail_w = ui.available_width();
        let gap = ui.spacing().item_spacing.x;
        let galley = ui.painter().layout_no_wrap(
            btn_label.to_owned(),
            FontId::proportional(12.5),
            Color32::PLACEHOLDER,
        );
        let btn_w = 108.0_f32.max(galley.size().x + 28.0);
        let input_outer_w = (avail_w - label_w - btn_w - gap * 2.0).max(160.0);
        let input_inner_w = (input_outer_w - 20.0).max(24.0);

        ui.allocate_ui_with_layout(
            vec2(label_w, CONTROL_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(label)
                            .size(12.5)
                            .color(TEXT_SECONDARY)
                            .strong(),
                    )
                    .truncate(),
                );
            },
        );

        ui.add(
            egui::TextEdit::singleline(value)
                .font(TextStyle::Monospace)
                .desired_width(input_inner_w)
                .min_size(vec2(input_outer_w, CONTROL_HEIGHT))
                .margin(Margin::symmetric(10, 6)),
        );

        if styled_button_impl(
            ui,
            true,
            btn_label,
            BG_ELEVATED,
            BG_HOVER,
            BG_SELECTED,
            BORDER_STRONG,
            TEXT_PRIMARY,
            btn_w,
        )
        .clicked()
        {
            clicked = true;
        }
    });
    clicked
}

/// Renders an aligned control row using the exact same `label_w` column width as `path_picker_row`.
pub fn labeled_control_row(
    ui: &mut Ui,
    label: &str,
    label_w: f32,
    add_control: impl FnOnce(&mut Ui),
) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            vec2(label_w, CONTROL_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(label)
                            .size(12.5)
                            .color(TEXT_SECONDARY)
                            .strong(),
                    )
                    .truncate(),
                );
            },
        );
        add_control(ui);
    });
}

/// Sleek circular Wine-Red numbered step badge with bold title and clear wrapped body copy.
pub fn step_badge(ui: &mut Ui, number: &str, title: &str, body: &str) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        let (badge_rect, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
        if ui.is_rect_visible(badge_rect) {
            let p = ui.painter();
            let center = badge_rect.center();
            let radius = 12.5;
            p.circle_filled(center, radius, ACCENT_WINE);
            p.circle_stroke(center, radius, Stroke::new(1.2, ACCENT_WINE_BRIGHT));
            let galley = p.layout_no_wrap(number.to_owned(), bold_font(ui, 12.5), Color32::WHITE);
            p.galley(
                pos2(
                    center.x - galley.size().x * 0.5,
                    center.y - galley.size().y * 0.5,
                ),
                galley,
                Color32::WHITE,
            );
        }

        ui.vertical(|ui| {
            ui.set_min_width(ui.available_width().max(0.0));
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(
                egui::Label::new(RichText::new(title).size(13.5).color(TEXT_PRIMARY).strong())
                    .wrap(),
            );
            ui.add(
                egui::Label::new(RichText::new(body).size(12.0).color(TEXT_SECONDARY)).wrap(),
            );
        });
    });
}

/// Renders side-by-side 50/50 columns when `available_width >= min_two_col_width`,
/// and stacks cleanly into full-width single column when narrower.
pub fn responsive_two_columns(
    ui: &mut Ui,
    min_two_col_width: f32,
    left: impl FnOnce(&mut Ui),
    right: impl FnOnce(&mut Ui),
) {
    if ui.available_width() >= min_two_col_width {
        ui.columns(2, |cols| {
            cols[0].set_min_width(cols[0].available_width().max(0.0));
            cols[1].set_min_width(cols[1].available_width().max(0.0));
            left(&mut cols[0]);
            right(&mut cols[1]);
        });
    } else {
        left(ui);
        ui.add_space(12.0);
        right(ui);
    }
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
    enabled: bool,
    label: &str,
    fill: Color32,
    hover_fill: Color32,
    active_fill: Color32,
    border: Color32,
    text_color: Color32,
    min_width: f32,
) -> Response {
    let enabled = enabled && ui.is_enabled();
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(12.5),
        Color32::PLACEHOLDER,
    );
    let pad_x = 14.0;
    let width = (galley.size().x + pad_x * 2.0).max(min_width).max(CONTROL_HEIGHT);

    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, mut resp) = ui.allocate_exact_size(vec2(width, CONTROL_HEIGHT), sense);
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
    accent_button_enabled(ui, true, label)
}

/// Wine-Red primary accent CTA button with inline enabled state (wraps cleanly in `horizontal_wrapped`).
pub fn accent_button_enabled(ui: &mut Ui, enabled: bool, label: &str) -> Response {
    styled_button_impl(
        ui,
        enabled,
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
    violet_button_enabled(ui, true, label)
}

/// Spectral Violet secondary accent CTA button with inline enabled state (wraps cleanly in `horizontal_wrapped`).
pub fn violet_button_enabled(ui: &mut Ui, enabled: bool, label: &str) -> Response {
    styled_button_impl(
        ui,
        enabled,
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
        true,
        label,
        BG_ELEVATED,
        BG_HOVER,
        BG_SELECTED,
        BORDER_SUBTLE,
        TEXT_PRIMARY,
        72.0,
    )
}

/// Outlined Obsidian secondary button with crisp high-contrast border (uniform 30px height).
#[allow(dead_code)]
pub fn outlined_button(ui: &mut Ui, label: &str) -> Response {
    outlined_button_enabled(ui, true, label)
}

/// Outlined Obsidian secondary button with inline enabled state (wraps cleanly in `horizontal_wrapped`).
pub fn outlined_button_enabled(ui: &mut Ui, enabled: bool, label: &str) -> Response {
    styled_button_impl(
        ui,
        enabled,
        label,
        BG_INPUT,
        BG_HOVER,
        BG_SELECTED,
        Color32::from_rgb(104, 92, 132),
        TEXT_PRIMARY,
        88.0,
    )
}

/// Destructive crimson-wine button (uniform 30px height).
pub fn danger_button(ui: &mut Ui, label: &str) -> Response {
    styled_button_impl(
        ui,
        true,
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
    ui.horizontal_top(|ui| {
        let (bar_rect, _) = ui.allocate_exact_size(vec2(3.5, 22.0), Sense::hover());
        if ui.is_rect_visible(bar_rect) {
            ui.painter()
                .rect_filled(bar_rect, CornerRadius::same(2), ACCENT_WINE_BRIGHT);
        }
        ui.vertical(|ui| {
            ui.set_min_width(ui.available_width().max(0.0));
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(
                egui::Label::new(RichText::new(title).size(14.5).color(TEXT_PRIMARY).strong())
                    .wrap(),
            );
            if let Some(sub) = subtitle {
                ui.add(egui::Label::new(RichText::new(sub).size(11.5).color(TEXT_MUTED)).wrap());
            }
        });
    });
    ui.add_space(6.0);
}

/// Sidebar navigation button with left Wine-Red active indicator and optional pill tag.
#[allow(dead_code)]
pub fn sidebar_nav_item(
    ui: &mut Ui,
    label: &str,
    tag: Option<&str>,
    selected: bool,
) -> Response {
    sidebar_nav_item_accent(ui, label, tag, selected, false)
}

/// Sidebar navigation button with optional highlighted accent tag pill (e.g. `USB`).
pub fn sidebar_nav_item_accent(
    ui: &mut Ui,
    label: &str,
    tag: Option<&str>,
    selected: bool,
    highlight_tag: bool,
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
            let (tag_bg, tag_tc, tag_border) = if selected {
                (
                    Color32::from_rgba_unmultiplied(205, 34, 76, 56),
                    ACCENT_WINE_SOFT,
                    Some(Stroke::new(1.0, ACCENT_WINE_BRIGHT)),
                )
            } else if highlight_tag {
                (
                    Color32::from_rgba_unmultiplied(139, 92, 246, 48),
                    Color32::from_rgb(208, 188, 255),
                    Some(Stroke::new(1.0, ACCENT_VIOLET)),
                )
            } else {
                (BG_ELEVATED, TEXT_MUTED, None)
            };

            let tag_galley = p.layout_no_wrap(
                tag_text.to_owned(),
                if highlight_tag {
                    bold_font(ui, 10.0)
                } else {
                    FontId::proportional(10.0)
                },
                tag_tc,
            );
            let tw = tag_galley.size().x + 11.0;
            let th = 18.0;
            let tag_rect = Rect::from_min_size(
                pos2(rect.right() - tw - 8.0, rect.center().y - th * 0.5),
                vec2(tw, th),
            );
            p.rect_filled(tag_rect, CornerRadius::same(9), tag_bg);
            if let Some(st) = tag_border {
                p.rect_stroke(tag_rect, CornerRadius::same(9), st, StrokeKind::Inside);
            }
            p.galley(
                pos2(
                    tag_rect.center().x - tag_galley.size().x * 0.5,
                    tag_rect.center().y - tag_galley.size().y * 0.5,
                ),
                tag_galley,
                tag_tc,
            );
        }
    }

    resp
}

/// Crisp Fluent progress bar with Wine/Semantic fill and high-contrast WCAG AA overlay caption.
pub fn progress_bar(ui: &mut Ui, fraction: f32, fill: Color32, caption: Option<&str>) {
    let clamped = fraction.clamp(0.0, 1.0);
    let width = ui.available_width().max(40.0);
    let height = if caption.is_some() { 22.0 } else { 10.0 };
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

        let fill_w = if clamped > 0.002 {
            (rect.width() * clamped).max(8.0).min(rect.width())
        } else {
            0.0
        };
        let fill_rect = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));

        if fill_w > 0.0 {
            p.rect_filled(fill_rect, CornerRadius::same(6), fill);
            paint_top_specular(p, fill_rect, 4.0);
        }

        if let Some(txt) = caption {
            let luma =
                (0.299 * fill.r() as f32 + 0.587 * fill.g() as f32 + 0.114 * fill.b() as f32)
                    / 255.0;
            let is_bright_fill = luma >= 0.48;
            let font = bold_font(ui, 11.5);
            let sample = p.layout_no_wrap(txt.to_owned(), font.clone(), TEXT_PRIMARY);
            let text_pos = pos2(
                rect.center().x - sample.size().x * 0.5,
                rect.center().y - sample.size().y * 0.5,
            );

            if is_bright_fill && clamped >= 0.45 {
                // Dark crisp #09090E bold text over bright amber/emerald fill,
                // split-clipped so any overhang onto dark BG_INPUT stays light.
                let dark_galley = p.layout_no_wrap(txt.to_owned(), font.clone(), BG_VOID);
                p.with_clip_rect(fill_rect)
                    .galley(text_pos, dark_galley, BG_VOID);

                if fill_w < rect.width() {
                    let unfilled_rect = Rect::from_min_max(
                        pos2(rect.left() + fill_w, rect.top()),
                        rect.max,
                    );
                    let light_galley = p.layout_no_wrap(txt.to_owned(), font, TEXT_PRIMARY);
                    p.with_clip_rect(unfilled_rect)
                        .galley(text_pos, light_galley, TEXT_PRIMARY);
                }
            } else {
                if fill_w > 0.0 && is_bright_fill {
                    let dark_galley = p.layout_no_wrap(txt.to_owned(), font.clone(), BG_VOID);
                    p.with_clip_rect(fill_rect)
                        .galley(text_pos, dark_galley, BG_VOID);
                    let unfilled_rect = Rect::from_min_max(
                        pos2(rect.left() + fill_w, rect.top()),
                        rect.max,
                    );
                    let light_galley = p.layout_no_wrap(txt.to_owned(), font, TEXT_PRIMARY);
                    p.with_clip_rect(unfilled_rect)
                        .galley(text_pos, light_galley, TEXT_PRIMARY);
                } else {
                    let shadow_col = Color32::from_black_alpha(170);
                    let shadow_galley =
                        p.layout_no_wrap(txt.to_owned(), font.clone(), shadow_col);
                    p.galley(text_pos + vec2(0.0, 1.0), shadow_galley, shadow_col);
                    let fg_galley = p.layout_no_wrap(txt.to_owned(), font, Color32::WHITE);
                    p.galley(text_pos, fg_galley, Color32::WHITE);
                }
            }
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

    let v12_wide: Vec<u16> = OsStr::new("DarkSkull ISO Studio v1.2 — Windows 11 26H2")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let legacy_wide: Vec<u16> = OsStr::new("DarkSkull ISO Studio")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let hwnd: HWND = unsafe {
        let found = FindWindowW(std::ptr::null(), v12_wide.as_ptr());
        if !found.is_null() {
            found
        } else {
            let legacy = FindWindowW(std::ptr::null(), legacy_wide.as_ptr());
            if !legacy.is_null() {
                legacy
            } else {
                GetForegroundWindow()
            }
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
        let style = ctx.style();
        assert_eq!(style.visuals.panel_fill, BG_VOID);
        assert_eq!(style.visuals.selection.bg_fill, BG_SELECTED);
        assert_eq!(style.visuals.widgets.inactive.bg_fill, BG_ELEVATED);
        assert_eq!(
            style.visuals.widgets.inactive.bg_stroke,
            Stroke::new(1.2, Color32::from_rgb(104, 92, 132))
        );
    }

    #[test]
    fn new_layout_and_contrast_helpers_render_cleanly() {
        let ctx = egui::Context::default();
        apply_obsidian_theme(&ctx);
        let mut path_val = r"C:\Users\Drakksz\Documents\Windows11-26H2-DarkSkull.iso".to_string();
        let mut observed_card_w = 0.0_f32;
        let mut observed_inner_min_w = 0.0_f32;
        let mut observed_step_w = 0.0_f32;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 820.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                full_width_card(ui, card_frame(), |ui| {
                    observed_card_w = ui.available_width();
                    let _ = path_picker_row(ui, "Target ISO", 104.0, &mut path_val, "Browse");
                    let pre_step = ui.min_rect().width();
                    step_badge(ui, "1", "Step 1", "Wrapped instruction text.");
                    observed_step_w = ui.min_rect().width() - pre_step;
                    progress_bar(ui, 0.99, WARNING, Some("7.29 GiB / 7.30 GiB"));
                    progress_bar(ui, 0.55, SUCCESS, Some("55%"));
                    observed_inner_min_w = ui.min_rect().width();
                });
                responsive_two_columns(
                    ui,
                    940.0,
                    |ui| {
                        full_width_card(ui, card_frame(), |ui| {
                            ui.label("Left");
                        });
                    },
                    |ui| {
                        full_width_card(ui, card_frame(), |ui| {
                            ui.label("Right");
                        });
                    },
                );
            });
        });
        assert!(observed_card_w > 1200.0, "expected full-width card, got {observed_card_w}");
        assert!(
            observed_inner_min_w <= observed_card_w + 1.0,
            "card inner content overflowed: {observed_inner_min_w} > {observed_card_w} (step_delta={observed_step_w})"
        );
    }
}
